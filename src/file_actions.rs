//! File pickers and all pending requests belong to the originating SSH tab.
use super::*;
use crate::files::{self, FileAction as F, Kind, Operation as Op, Update};

impl Tide {
    pub(super) fn file_request(&mut self, op: Op) {
        if !self.live || self.files.locked() {
            return;
        }
        let job = self.files.start(op);
        if !self
            .pipe
            .as_ref()
            .is_some_and(|p| p.tx.try_send(Input::Files(Box::new(job))).is_ok())
        {
            self.files
                .update(Update::Failed("暂时无法发送文件请求，请重试".into()));
        }
    }
    pub(super) fn file_event(&mut self, event: Update) {
        if self.files.busy.is_none() {
            return;
        }
        let uploaded = self.files.uploading && matches!(event, Update::Finished(_));
        if !matches!(event, Update::Progress(..))
            && let Some(reply) = self.pipe.as_mut().and_then(|p| p.finder_reply.take())
        {
            let _ = reply.send(matches!(event, Update::Finished(_)));
        }
        self.files.update(event);
        if uploaded || (!self.files.open && self.files.busy.is_none()) {
            self.notice = self.files.message.clone();
        }
        if !self.files.open {
            self.files.entries = Vec::new();
        } else if uploaded {
            self.file_request(Op::List(self.files.path.clone()));
        }
    }
    pub(super) fn file_scroll(&mut self, e: &ScrollEvent, w: &mut Window, cx: &mut Context<Self>) {
        let layout = self.layout(w, self.now());
        if self.panel.is_some()
            || !self.files.open
            || !layout
                .files_bounds()
                .contains(e.position.x.into(), e.position.y.into())
        {
            return;
        }
        self.files.scrolling += f32::from(e.delta.pixel_delta(px(32.)).y);
        let rows = (self.files.scrolling / 32.) as isize;
        if rows != 0 {
            self.files.scrolling -= rows as f32 * 32.;
            self.move_files(rows.saturating_neg(), layout.file_rows());
            cx.notify();
        }
    }
    fn move_files(&mut self, delta: isize, page: usize) {
        let max = self.files.visible().len().saturating_sub(page);
        self.files.offset = self
            .files
            .offset
            .min(max)
            .saturating_add_signed(delta)
            .min(max);
    }
    pub(super) fn go_to_directory(&mut self, cx: &mut Context<Self>) {
        let path = self.fields[6].read(cx).value();
        if path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control) {
            self.message = "请输入有效的远程目录".into();
            cx.notify();
            return;
        }
        let path = if path == "~" {
            ".".to_string()
        } else if let Some(rest) = path.strip_prefix("~/") {
            format!("./{rest}")
        } else if path.starts_with('/') || self.files.path.is_empty() {
            path
        } else {
            files::join(&self.files.path, &path)
        };
        self.show(None, cx);
        self.file_request(Op::List(path));
    }
    pub(super) fn file_action(&mut self, action: F, w: &mut Window, cx: &mut Context<Self>) {
        if self.panel.is_some() {
            return;
        }
        if action == F::Toggle {
            if !self.live {
                if self.pipe.is_none() {
                    self.files.open = true;
                    self.host_list("选择主机，登录后自动打开 SFTP", cx);
                }
                return;
            }
            self.files.open = !self.files.open;
            if self.files.open && !self.files.locked() {
                self.file_action(F::Refresh, w, cx);
            } else if !self.files.open {
                self.files.entries = Vec::new();
            }
            return;
        }
        if !self.live || !self.files.open {
            return;
        }
        match action {
            F::Cancel => {
                self.files.cancel();
                self.files.message = "正在取消…".into();
            }
            F::Page(next) => {
                let n = self.layout(w, self.now()).file_rows();
                self.move_files(if next { n as isize } else { -(n as isize) }, n);
            }
            _ if self.files.locked() => {}
            F::Up => {
                let parent = self
                    .files
                    .path
                    .rsplit_once('/')
                    .map(|(p, _)| p)
                    .filter(|p| !p.is_empty())
                    .unwrap_or("/");
                self.file_request(Op::List(parent.into()))
            }
            F::Home => self.file_request(Op::List(".".into())),
            F::Refresh => {
                let path = if self.files.path.is_empty() {
                    ".".into()
                } else {
                    self.files.path.clone()
                };
                self.file_request(Op::List(path));
            }
            F::Hidden => {
                self.files.hidden = !self.files.hidden;
                self.files.offset = 0;
            }
            F::Enter(index) => {
                let Some(entry) = self.files.visible().get(index) else {
                    return;
                };
                match entry.kind {
                    Kind::Directory | Kind::Link => {
                        self.file_request(Op::List(files::join(&self.files.path, &entry.name)))
                    }
                    Kind::File => self.pick_file(Some(entry.name.clone()), cx),
                    Kind::Other => {}
                }
            }
            F::Upload if !self.files.path.is_empty() => self.pick_file(None, cx),
            F::EditPath => {
                self.message.clear();
                self.fields[6].update(cx, |f, cx| f.set(self.files.path.clone(), cx));
                self.show(Some(Panel::FilePath), cx)
            }
            _ => {}
        }
    }

    fn upload_file(&mut self, local: std::path::PathBuf, dir: &str) {
        let Some(name) = local
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.contains('\\') && !s.chars().any(char::is_control))
        else {
            self.files
                .update(Update::Failed("本机文件名无法用于 SFTP".into()));
            return;
        };
        let remote = files::join(dir, name);
        self.file_request(Op::Upload { local, remote });
    }

    pub(super) fn file_drag_ready(&self) -> bool {
        self.front
            && self.live
            && self.panel.is_none()
            && self.fading.is_none()
            && self.files.open
            && !self.files.locked()
            && !self.files.path.is_empty()
    }

    pub(super) fn upload_target(&self, l: Layout, cx: &mut Context<Self>) -> gpui::Div {
        let area = l.files_bounds();
        let target = div()
            .absolute()
            .left(px(area.x))
            .top(px(area.y))
            .w(px(area.w))
            .h(px(area.h))
            // GPUI 0.3 translates FileDrop to a move *after* it decides the
            // input modality. After a shortcut or typing in the terminal,
            // replay that first motion once or GPUI suppresses hover and drop.
            .on_drag_move::<gpui::ExternalPaths>(|drag, w, cx| {
                if w.last_input_was_keyboard() {
                    let event = drag.event.clone();
                    w.defer(cx, move |w, cx| {
                        if w.last_input_was_keyboard() && cx.has_active_drag() {
                            w.dispatch_event(gpui::PlatformInput::MouseMove(event), cx);
                        }
                    });
                }
            })
            .on_drop(cx.listener(Self::upload_drop));
        // Install the drop listener unconditionally so even a quick drop
        // works before the next frame. Construct the hint only during a drag.
        if !cx.has_active_drag() {
            return target;
        }
        let theme = l.settings.theme;
        let accent = color(theme, MINT);
        let warning = color(theme, crate::demo::RED);
        let label = |single: bool, text: &'static str, tint| {
            div()
                .absolute()
                .size_full()
                .rounded(px(19.))
                .border_2()
                .border_color(rgb(tint))
                .bg(rgba((tint << 8) | 0x12))
                .opacity(0.)
                .drag_over::<gpui::ExternalPaths>(move |style, paths, _, _| {
                    if (paths.paths().len() == 1) == single {
                        style.opacity(1.)
                    } else {
                        style
                    }
                })
                .child(
                    div()
                        .absolute()
                        .left(px(8.))
                        .right(px(8.))
                        .bottom(px(6.))
                        .py(px(5.))
                        .px(px(10.))
                        .rounded(px(11.))
                        .bg(rgb(color(theme, BASE)))
                        .text_center()
                        .text_size(px(13.))
                        .line_height(px(21.))
                        .text_color(rgb(tint))
                        .child(text)
                        .child(
                            div()
                                .font_family("Menlo")
                                .text_size(px(12.))
                                .text_color(rgb(color(theme, crate::demo::FG)))
                                .truncate()
                                .text_ellipsis_middle()
                                .child(self.files.path.clone()),
                        ),
                )
        };
        target
            .child(label(true, "松开以上传到当前目录", accent))
            .child(label(false, "每次请拖入一个普通文件", warning))
    }

    // Dropping on a row always targets the directory displayed in the path
    // bar. Entering a subdirectory still requires a deliberate click.
    pub(super) fn upload_drop(
        &mut self,
        paths: &gpui::ExternalPaths,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.file_drag_ready() {
            return;
        }
        if let [path] = paths.paths() {
            self.upload_file(path.clone(), &self.files.path.clone());
        } else {
            self.files
                .update(Update::Failed("每次请拖入一个普通文件".into()));
        }
        cx.notify();
    }

    pub(super) fn drag_download(&mut self, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        if !self.file_drag_ready() || cx.has_active_drag() {
            return;
        }
        let Some(entry) = self
            .files
            .visible()
            .get(index)
            .filter(|e| e.kind == Kind::File)
        else {
            return;
        };
        let Some(generation) = self.pipe.as_ref().map(|p| p.generation) else {
            return;
        };
        // Snapshot the remote path before handing off to the OS. Finder can
        // request the contents later, after a directory or tab switch.
        let remote = files::join(&self.files.path, &entry.name);
        let (offer, dropped) = tokio::sync::oneshot::channel();
        if !begin_drag(w, &entry.name, offer, cx) {
            self.files
                .update(Update::Failed("无法开始拖动，点文件可另存为".into()));
            cx.notify();
            return;
        }
        cx.spawn(async move |tab, cx| {
            let Ok(target) = dropped.await else { return }; // drag cancelled
            let Ok(Some(done)) = tab.update(cx, |t, cx| {
                if !t.live || t.pipe.as_ref()?.generation != generation {
                    return None;
                }
                if t.files.locked() {
                    t.notice = "文件操作进行中，请稍后再拖出下载".into();
                    cx.notify();
                    return None;
                }
                t.file_request(Op::Download {
                    local: target.local.clone(),
                    remote,
                });
                cx.notify();
                t.files.busy.as_ref()?;
                let (reply, done) = tokio::sync::oneshot::channel();
                t.pipe.as_mut()?.finder_reply = Some(reply);
                Some(done)
            }) else {
                return;
            };
            // Success means the worker published the completed file. A closed
            // pipe also drops its sender, resolving Finder with an error.
            target.finish(done.await.unwrap_or(false));
        })
        .detach();
    }

    fn pick_file(&mut self, download: Option<String>, cx: &mut Context<Self>) {
        let Some(generation) = self.pipe.as_ref().map(|p| p.generation) else {
            return;
        };
        let dir = self.files.path.clone();
        let save = download.as_ref().map(|name| {
            let folder = std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Downloads");
            cx.prompt_for_new_path(&folder, Some(name))
        });
        let choose = download.is_none().then(|| {
            cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("上传".into()),
            })
        });
        self.files.choosing = true;
        self.files.error = false;
        cx.spawn(async move |view, cx| {
            let selection = match (save, choose) {
                (Some(picker), _) => picker.await.ok().and_then(|r| r.ok()),
                (_, Some(picker)) => picker
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .map(|v| v.and_then(|mut a| a.pop())),
                _ => None,
            };
            let _ = view.update(cx, |t, cx| {
                if !t.live || t.pipe.as_ref().map(|p| p.generation) != Some(generation) {
                    return;
                }
                t.files.choosing = false;
                cx.notify();
                match selection {
                    None => t.files.update(Update::Failed("无法打开文件选择器".into())),
                    Some(None) => {}
                    Some(Some(local)) => {
                        if let Some(name) = download {
                            t.file_request(Op::Download {
                                local,
                                remote: files::join(&dir, &name),
                            });
                        } else {
                            t.upload_file(local, &dir);
                        }
                    }
                }
            });
        })
        .detach();
    }
}

fn begin_drag(w: &Window, name: &str, offer: crate::file_promise::Offer, _cx: &gpui::App) -> bool {
    #[cfg(all(test, feature = "ui-tests"))]
    if let Some(finder) = _cx.try_global::<window_tests::Finder>() {
        finder.record(name, offer);
        return true;
    }
    crate::file_promise::begin(w, name, offer)
}
