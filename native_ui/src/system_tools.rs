mod extension_install;
pub(crate) use extension_install::format_chromium_onboarding_details;
use extension_install::*;
mod extension_archive;
use extension_archive::*;

use crate::{file_dialogs, native_window, DecisionWindow, SystemWindow, WorkbenchWindow};
use hls_client::{CoreCommand, CoreEvent, CorePipeRequest, CorePipeResponse, EventEnvelope};
use slint::ComponentHandle;
use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

const DEFAULT_GITHUB_RELEASES_URL: &str =
    "https://github.com/ciaooo55/hls-downloader/releases/latest";
const EMBEDDED_TERMS_MD: &str = include_str!("../../TERMS.md");
const EMBEDDED_PRIVACY_MD: &str = include_str!("../../PRIVACY.md");
const CHROMIUM_UNPACKED_GUIDE: &str =
    "已自动解压扩展目录并打开文件夹：请在浏览器扩展页开启「开发者模式」→ 点击「加载解压缩的扩展程序」选择该文件夹";
const CHROMIUM_DIRECTORY_GUIDE: &str =
    "已打开扩展目录：请在浏览器扩展页开启「开发者模式」→ 点击「加载解压缩的扩展程序」选择该文件夹";
const FIREFOX_DEBUGGING_URL: &str = "about:debugging#/runtime/this-firefox";
const MAX_EXTENSION_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXTENSION_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const MAX_EXTENSION_ENTRIES: usize = 2048;
/// The only update error code Core emits (`native_shell/src/download_worker/updates.rs`).
const UPDATE_FAILED_CODE: &str = "update_failed";

type PathQueryHook = Box<dyn Fn() -> Option<PathBuf>>;
type StrActionHook = Box<dyn Fn(&str) -> Result<(), String>>;
type PathActionHook = Box<dyn Fn(&Path) -> Result<(), String>>;
type BrowserPageHook = Box<dyn Fn() -> Option<&'static str>>;
type BoolActionHook = Box<dyn Fn() -> bool>;

struct SystemHooks {
    install_root: PathQueryHook,
    local_app_data: PathQueryHook,
    current_dir: PathQueryHook,
    open_target: StrActionHook,
    reveal_file: PathActionHook,
    copy_clipboard: StrActionHook,
    open_chromium_extensions: BrowserPageHook,
    open_firefox_debugging: BoolActionHook,
}

impl SystemHooks {
    fn live() -> Self {
        Self {
            install_root: Box::new(hls_client::install_root),
            local_app_data: Box::new(local_app_data_dir),
            current_dir: Box::new(|| std::env::current_dir().ok()),
            open_target: Box::new(file_dialogs::open),
            reveal_file: Box::new(reveal_file_in_explorer),
            copy_clipboard: Box::new(file_dialogs::write_clipboard_text),
            open_chromium_extensions: Box::new(open_extensions_page),
            open_firefox_debugging: Box::new(open_firefox_debugging_page),
        }
    }
}

enum Decision {
    Duplicate {
        task_id: String,
        action: String,
        message: String,
    },
    Confirm {
        tag: String,
        heading: String,
        message: String,
        confirm_label: String,
        danger: bool,
        owner_system: bool,
        on_confirm: Option<Box<dyn FnOnce()>>,
    },
}

pub struct SystemTools {
    main: WorkbenchWindow,
    window: RefCell<Option<SystemWindow>>,
    decision: RefCell<Option<DecisionWindow>>,
    page: RefCell<String>,
    /// Detail from the last `BrowserStatus` event; until one arrives the page shows
    /// the workbench's connection summary.
    browser_status: RefCell<Option<String>>,
    notice: RefCell<String>,
    notice_tone: RefCell<String>,
    can_download: Cell<bool>,
    can_install: Cell<bool>,
    can_open_release: Cell<bool>,
    signing_configured: Cell<bool>,
    about_showing_legal: Cell<bool>,
    busy: Cell<bool>,
    decision_busy: Cell<bool>,
    decisions: RefCell<VecDeque<Decision>>,
    notices: RefCell<VecDeque<String>>,
    seen: RefCell<VecDeque<u64>>,
    handoffs: RefCell<String>,
    update: RefCell<String>,
    release_url: RefCell<Option<String>>,
    pending: RefCell<HashSet<u64>>,
    handoff_request: Cell<Option<u64>>,
    decision_request: Cell<Option<u64>>,
    update_request: Cell<Option<u64>>,
    hooks: SystemHooks,
    request: Rc<dyn Fn(CorePipeRequest) -> bool>,
    id: Rc<dyn Fn() -> u64>,
}

impl SystemTools {
    #[cfg(test)]
    pub(crate) fn has_allocated_windows(&self) -> bool {
        self.window.borrow().is_some() || self.decision.borrow().is_some()
    }

    pub fn sync_appearance(&self) {
        if let Some(window) = self.window.borrow().as_ref() {
            native_window::inherit_appearance(window, &self.main);
        }
        if let Some(decision) = self.decision.borrow().as_ref() {
            native_window::inherit_appearance(decision, &self.main);
        }
    }

    /// Unrelated Core errors and toasts reach every controller; only a visible system
    /// window shows them in its footer so a later open does not surface a stale message.
    fn window_visible(&self) -> bool {
        self.window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.window().is_visible())
    }

    pub fn keeps_ui_alive(&self) -> bool {
        self.window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.window().is_visible())
            || self
                .decision
                .borrow()
                .as_ref()
                .is_some_and(|d| d.window().is_visible())
            || !self.decisions.borrow().is_empty()
            || !self.pending.borrow().is_empty()
    }

    pub fn new(
        main: WorkbenchWindow,
        request: Rc<dyn Fn(CorePipeRequest) -> bool>,
        id: Rc<dyn Fn() -> u64>,
    ) -> Result<Rc<Self>, slint::PlatformError> {
        Self::new_with_hooks(main, request, id, SystemHooks::live())
    }

    fn new_with_hooks(
        main: WorkbenchWindow,
        request: Rc<dyn Fn(CorePipeRequest) -> bool>,
        id: Rc<dyn Fn() -> u64>,
        hooks: SystemHooks,
    ) -> Result<Rc<Self>, slint::PlatformError> {
        Ok(Rc::new(Self {
            main,
            window: RefCell::new(None),
            decision: RefCell::new(None),
            page: RefCell::new("browser".into()),
            browser_status: RefCell::new(None),
            notice: RefCell::new(String::new()),
            notice_tone: RefCell::new("warning".into()),
            can_download: Cell::new(false),
            can_install: Cell::new(false),
            can_open_release: Cell::new(false),
            signing_configured: Cell::new(has_embedded_signing_pin()),
            about_showing_legal: Cell::new(false),
            busy: Cell::new(false),
            decision_busy: Cell::new(false),
            decisions: RefCell::new(VecDeque::new()),
            notices: RefCell::new(VecDeque::new()),
            seen: RefCell::new(VecDeque::new()),
            handoffs: RefCell::new(String::new()),
            update: RefCell::new("尚未检查更新".into()),
            release_url: RefCell::new(None),
            pending: RefCell::new(HashSet::new()),
            handoff_request: Cell::new(None),
            decision_request: Cell::new(None),
            update_request: Cell::new(None),
            hooks,
            request,
            id,
        }))
    }

    fn ensure_window(self: &Rc<Self>) -> Result<SystemWindow, slint::PlatformError> {
        if let Some(existing) = self.window.borrow().as_ref() {
            return Ok(existing.clone_strong());
        }
        let window = SystemWindow::new()?;
        window
            .window()
            .set_size(slint::LogicalSize::new(780.0, 560.0));
        native_window::inherit_appearance(&window, &self.main);
        window.set_page(self.page.borrow().clone().into());
        window.set_browser_status(self.browser_status_text().into());
        window.set_notice(self.notice.borrow().clone().into());
        window.set_notice_tone(self.notice_tone.borrow().clone().into());
        window.set_can_download(self.can_download.get());
        window.set_can_install(self.can_install.get());
        window.set_can_open_release(self.can_open_release.get());
        window.set_busy(self.busy.get());
        window.set_content(self.current_content().into());
        window.set_showing_legal(self.about_showing_legal.get());
        self.bind_window(&window);
        *self.window.borrow_mut() = Some(window.clone_strong());
        Ok(window)
    }

    fn ensure_decision(self: &Rc<Self>) -> Result<DecisionWindow, slint::PlatformError> {
        if let Some(existing) = self.decision.borrow().as_ref() {
            return Ok(existing.clone_strong());
        }
        let decision = DecisionWindow::new()?;
        decision
            .window()
            .set_size(slint::LogicalSize::new(480.0, 220.0));
        decision.set_busy(self.decision_busy.get());
        let weak = Rc::downgrade(self);
        decision.on_decided(move |accepted| {
            if let Some(this) = weak.upgrade() {
                this.decide(accepted);
            }
        });
        let weak = Rc::downgrade(self);
        decision.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                this.decide(false);
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
        *self.decision.borrow_mut() = Some(decision.clone_strong());
        Ok(decision)
    }

    fn bind_window(self: &Rc<Self>, window: &SystemWindow) {
        let weak = Rc::downgrade(self);
        window.on_action(move |action| {
            if let Some(this) = weak.upgrade() {
                this.action(&action);
            }
        });
        let weak = Rc::downgrade(self);
        window.window().on_close_requested(move || {
            if let Some(this) = weak.upgrade() {
                this.close();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_busy(busy);
        }
    }

    fn set_can_download(&self, value: bool) {
        self.can_download.set(value);
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_can_download(value);
        }
    }

    fn set_can_install(&self, value: bool) {
        self.can_install.set(value);
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_can_install(value);
        }
    }

    fn set_can_open_release(&self, value: bool) {
        self.can_open_release.set(value);
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_can_open_release(value);
        }
    }

    fn set_notice(&self, tone: &str, text: impl Into<String>) {
        let text = text.into();
        *self.notice_tone.borrow_mut() = tone.to_owned();
        *self.notice.borrow_mut() = text.clone();
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_notice_tone(tone.into());
            window.set_notice(text.into());
        }
    }

    fn clear_notice(&self) {
        self.notice.borrow_mut().clear();
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_notice("".into());
        }
    }

    fn set_browser_status(&self, status: String) {
        if let Some(window) = self.window.borrow().as_ref() {
            window.set_browser_status(status.as_str().into());
        }
        *self.browser_status.borrow_mut() = Some(status);
    }

    fn browser_status_text(&self) -> String {
        self.browser_status
            .borrow()
            .clone()
            .unwrap_or_else(|| self.main.get_browser_status().to_string())
    }

    fn set_decision_busy(&self, busy: bool) {
        self.decision_busy.set(busy);
        if let Some(decision) = self.decision.borrow().as_ref() {
            decision.set_busy(busy);
        }
    }

    fn close(&self) {
        if let Some(window) = self.window.borrow().as_ref() {
            let _ = window.hide();
        }
    }

    pub fn show(self: &Rc<Self>, page: &str) {
        *self.page.borrow_mut() = page.to_owned();
        self.about_showing_legal.set(false);
        let Ok(window) = self.ensure_window() else {
            return;
        };
        native_window::inherit_appearance(&window, &self.main);
        window.set_page(page.into());
        window.set_browser_status(self.browser_status_text().into());
        self.render();
        let _ = window.show();
        native_window::prepare_dialog(&window, true, true, native_window::hwnd(self.main.window()));
    }

    fn send(&self, command: CoreCommand) -> Option<u64> {
        let id = (self.id)();
        self.send_request(
            id,
            CorePipeRequest::Command {
                request_id: id,
                command,
            },
        )
        .then_some(id)
    }

    fn send_request(&self, id: u64, request: CorePipeRequest) -> bool {
        if !(self.request)(request) {
            self.set_notice("error", "命令队列已满，请稍后重试");
            return false;
        }
        self.pending.borrow_mut().insert(id);
        true
    }

    fn open_chromium_onboarding(&self) {
        let install_root = (self.hooks.install_root)();
        let local_app_data = (self.hooks.local_app_data)();
        let current_dir = (self.hooks.current_dir)();
        match resolve_chromium_extension(
            install_root.as_deref(),
            local_app_data.as_deref(),
            current_dir.as_deref(),
            env!("CARGO_PKG_VERSION"),
        ) {
            Ok(target) => {
                let path_display = target.path().to_string_lossy().into_owned();
                let copied = (self.hooks.copy_clipboard)(&path_display).is_ok();
                let folder_opened = (self.hooks.open_target)(&path_display);
                let browser_page = (self.hooks.open_chromium_extensions)();
                *self.handoffs.borrow_mut() = format_chromium_onboarding_details(
                    &path_display,
                    target.was_auto_unpacked(),
                    copied,
                    browser_page,
                );
                self.render();
                match folder_opened {
                    Ok(()) => {
                        let base = if target.was_auto_unpacked() {
                            CHROMIUM_UNPACKED_GUIDE
                        } else {
                            CHROMIUM_DIRECTORY_GUIDE
                        };
                        let suffix = match (copied, browser_page) {
                            (true, Some(_)) => "（目录路径已复制到剪贴板）",
                            (true, None) => {
                                "（路径已复制；请手动打开 edge://extensions 或 chrome://extensions）"
                            }
                            (false, Some(_)) => "",
                            (false, None) => "（请手动打开 edge://extensions 或 chrome://extensions）",
                        };
                        self.set_notice("success", format!("{base}{suffix}"));
                    }
                    Err(error) => self.set_notice("error", error),
                }
            }
            Err(error) => self.set_notice("error", error),
        }
    }

    fn open_firefox_onboarding(&self) {
        let install_root = (self.hooks.install_root)();
        let current_dir = (self.hooks.current_dir)();
        match locate_firefox_extension(
            install_root.as_deref(),
            current_dir.as_deref(),
            env!("CARGO_PKG_VERSION"),
        ) {
            Ok(target) => {
                let (select_path, explorer_result, is_archive) = match &target {
                    FirefoxExtensionTarget::Archive(zip_path) => (
                        zip_path.to_string_lossy().into_owned(),
                        (self.hooks.reveal_file)(zip_path),
                        true,
                    ),
                    FirefoxExtensionTarget::Directory(dir) => {
                        let manifest = dir.join("manifest.json");
                        (
                            manifest.to_string_lossy().into_owned(),
                            (self.hooks.open_target)(&dir.to_string_lossy()),
                            false,
                        )
                    }
                };
                let copied = (self.hooks.copy_clipboard)(&select_path).is_ok();
                let firefox_opened = (self.hooks.open_firefox_debugging)();
                *self.handoffs.borrow_mut() = format_firefox_onboarding_details(
                    &select_path,
                    is_archive,
                    copied,
                    firefox_opened,
                );
                self.render();
                match explorer_result {
                    Ok(()) => {
                        let message = if is_archive {
                            format!(
                                "已定位随包 Firefox 扩展包：请在 Firefox 打开 {FIREFOX_DEBUGGING_URL} → 点击「临时载入附加组件…」选择该 ZIP 包{}",
                                if copied { "（路径已复制到剪贴板）" } else { "" }
                            )
                        } else {
                            format!(
                                "已打开 Firefox 扩展构建目录：请在 Firefox 打开 {FIREFOX_DEBUGGING_URL} → 点击「临时载入附加组件…」选择 manifest.json{}",
                                if copied { "（路径已复制到剪贴板）" } else { "" }
                            )
                        };
                        self.set_notice("success", message);
                    }
                    Err(error) => self.set_notice("error", error),
                }
            }
            Err(error) => self.set_notice("error", error),
        }
    }

    fn open_release_page(&self) {
        let candidate = self.release_url.borrow().clone();
        let Some(url) = candidate.as_deref().and_then(sanitize_github_release_url) else {
            self.set_notice("error", "没有可用的官方 GitHub 发布页链接");
            return;
        };
        match (self.hooks.open_target)(&url) {
            Ok(()) => self.set_notice("success", format!("已在浏览器打开官方发布页：{url}")),
            Err(error) => self.set_notice("error", error),
        }
    }

    fn ensure_fallback_release_url(&self) -> String {
        if let Some(existing) = self
            .release_url
            .borrow()
            .as_deref()
            .and_then(sanitize_github_release_url)
        {
            self.set_can_open_release(true);
            return existing;
        }
        let fallback = DEFAULT_GITHUB_RELEASES_URL.to_owned();
        *self.release_url.borrow_mut() = Some(fallback.clone());
        self.set_can_open_release(true);
        fallback
    }

    /// Any failed update step falls back to the release page. Core reports no finer
    /// error code, so the UI does not guess a cause from the message text.
    fn apply_update_failure_guidance(&self, message: &str, install_log: Option<&str>) {
        self.set_can_download(false);
        self.set_can_install(false);
        let url = self.ensure_fallback_release_url();
        let mut summary = message.to_owned();
        if let Some(log) = install_log.filter(|log| !log.trim().is_empty()) {
            summary.push_str(&format!("\n日志：{log}"));
        }
        summary.push_str(if hls_client::portable_v7_root().is_some() {
            "\n\n可点击「打开发布页」查看便携包。MSI 安装版使用独立的数据目录。"
        } else {
            "\n\n自动升级未完成。可点击「打开发布页」下载最新 MSI 安装包手动升级。"
        });
        summary.push_str(&format!("\n官方发布页：{url}"));
        *self.update.borrow_mut() = summary;
        self.set_notice("error", message.to_owned());
    }

    fn action(self: &Rc<Self>, action: &str) {
        self.clear_notice();
        match action {
            "page:browser" => self.show("browser"),
            "page:notices" => self.show("notices"),
            "page:updates" => self.show("updates"),
            "page:about" => self.show("about"),
            "close" => self.close(),
            "clear_notices" => {
                self.notices.borrow_mut().clear();
                self.render();
            }
            "handoffs" => {
                let id = (self.id)();
                if self.send_request(
                    id,
                    CorePipeRequest::LoadHandoffs {
                        request_id: id,
                        handoff_id: None,
                        client_request_id: None,
                        pending_only: true,
                        paged: true,
                        after: None,
                    },
                ) {
                    self.handoff_request.set(Some(id));
                }
            }
            "check_update" => {
                if let Some(id) = self.send(CoreCommand::CheckUpdate { silent: false }) {
                    self.update_request.set(Some(id));
                    self.set_busy(true);
                }
            }
            "open_release" => self.open_release_page(),
            "download_update"
                if self.can_download.get() && self.signing_configured.get() && !self.busy.get() =>
            {
                if let Some(id) = self.send(CoreCommand::DownloadUpdate) {
                    self.update_request.set(Some(id));
                    self.set_busy(true);
                }
            }
            "install_update" if self.can_install.get() && !self.busy.get() => {
                let weak = Rc::downgrade(self);
                self.push_confirm(
                    "install_update",
                    "安装更新",
                    "将暂停活动任务并保存断点，退出当前程序后运行已校验的安装包。继续安装？".into(),
                    "安装更新",
                    false,
                    true,
                    Box::new(move || {
                        if let Some(this) = weak.upgrade() {
                            if this.can_install.get() && !this.busy.get() {
                                if let Some(id) = this.send(CoreCommand::InstallUpdate {
                                    workbench_pid: std::process::id(),
                                }) {
                                    this.update_request.set(Some(id));
                                    this.set_busy(true);
                                }
                            }
                        }
                    }),
                );
            }
            "chromium" => self.open_chromium_onboarding(),
            "firefox" => self.open_firefox_onboarding(),
            "logs" => {
                let path = hls_client::default_v7_database_path()
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join("logs");
                if let Err(error) = (self.hooks.open_target)(&path.to_string_lossy()) {
                    self.set_notice("error", error);
                }
            }
            "legal_docs" => {
                let next_showing = !self.about_showing_legal.get();
                self.about_showing_legal.set(next_showing);
                self.render();
                if next_showing {
                    self.set_notice(
                        "success",
                        "已显示《用户协议与免责声明》（TERMS.md）与《隐私政策》（PRIVACY.md）全文；再次点击可返回关于概览",
                    );
                } else {
                    self.set_notice("info", "已返回关于概览");
                }
            }
            _ => {}
        }
    }

    fn current_content(&self) -> String {
        match self.page.borrow().as_str() {
            "browser" => self.handoffs.borrow().clone(),
            "notices" => self
                .notices
                .borrow()
                .iter()
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n"),
            "updates" => self.update.borrow().clone(),
            _ if self.about_showing_legal.get() => {
                let install_root = (self.hooks.install_root)();
                let current_dir = (self.hooks.current_dir)();
                load_legal_and_privacy_text(install_root.as_deref(), current_dir.as_deref())
            }
            _ => format!(
                "版本 {}\n\nHTTP / HTTPS、FTP / SFTP、HLS / DASH、直播、边播边下、字幕与投屏。\n\n用户协议与隐私政策版本：{}\n配置与任务目录：{}",
                env!("CARGO_PKG_VERSION"),
                hls_client::LEGAL_TERMS_VERSION,
                hls_client::default_v7_database_path()
                    .parent()
                    .unwrap_or(Path::new("."))
                    .display()
            ),
        }
    }

    fn render(&self) {
        if let Some(window) = self.window.borrow().as_ref() {
            let page = window.get_page().to_string();
            *self.page.borrow_mut() = page;
            window.set_content(self.current_content().into());
            window.set_showing_legal(self.about_showing_legal.get());
        }
    }

    pub fn notify(&self, text: String) {
        let mut notices = self.notices.borrow_mut();
        notices.push_back(text.chars().take(8192).collect());
        while notices.len() > 128 {
            notices.pop_front();
        }
        drop(notices);
        self.render();
    }

    pub fn confirm(
        self: &Rc<Self>,
        tag: &str,
        heading: &str,
        message: String,
        confirm_label: &str,
        danger: bool,
        on_confirm: Box<dyn FnOnce()>,
    ) {
        self.push_confirm(
            tag,
            heading,
            message,
            confirm_label,
            danger,
            false,
            on_confirm,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_confirm(
        self: &Rc<Self>,
        tag: &str,
        heading: &str,
        message: String,
        confirm_label: &str,
        danger: bool,
        owner_system: bool,
        on_confirm: Box<dyn FnOnce()>,
    ) {
        let mut decisions = self.decisions.borrow_mut();
        if decisions.len() >= 32
            || decisions
                .iter()
                .any(|d| matches!(d, Decision::Confirm { tag: existing, .. } if existing == tag))
        {
            return;
        }
        decisions.push_back(Decision::Confirm {
            tag: tag.to_owned(),
            heading: heading.to_owned(),
            message,
            confirm_label: confirm_label.to_owned(),
            danger,
            owner_system,
            on_confirm: Some(on_confirm),
        });
        drop(decisions);
        self.show_decision();
    }

    pub fn event(self: &Rc<Self>, envelope: &EventEnvelope) {
        if envelope.sequence != 0 {
            let mut seen = self.seen.borrow_mut();
            if seen.contains(&envelope.sequence) {
                return;
            }
            seen.push_back(envelope.sequence);
            if seen.len() > 256 {
                seen.pop_front();
            }
        }
        match &envelope.event {
            CoreEvent::BrowserStatus {
                connected,
                version,
                browser,
                message,
            } => self.set_browser_status(format!(
                "{} · {} {}\n{}",
                if *connected { "已连接" } else { "未连接" },
                browser,
                version,
                message
            )),
            CoreEvent::Error { code, message } => {
                self.notify(message.clone());
                let update_failed = code == UPDATE_FAILED_CODE;
                if !update_failed && !self.window_visible() {
                    return;
                }
                if update_failed {
                    self.set_busy(false);
                    self.apply_update_failure_guidance(message, None);
                    self.render();
                } else {
                    self.set_notice("error", message.clone());
                }
            }
            CoreEvent::Toast { level, message } => {
                self.notify(message.clone());
                if self.window_visible() {
                    self.set_notice(level.as_str(), message.clone());
                }
            }
            CoreEvent::UpdateAvailable {
                current,
                latest,
                notes,
                release_url,
                installer_name,
                installer_size,
                sha256_verified,
            } => {
                let valid_release_url = sanitize_github_release_url(release_url);
                *self.release_url.borrow_mut() = valid_release_url.clone();
                self.set_can_open_release(valid_release_url.is_some());
                self.set_can_install(false);
                self.set_busy(false);
                if hls_client::portable_v7_root().is_some() {
                    let url = self.ensure_fallback_release_url();
                    self.set_can_download(false);
                    *self.update.borrow_mut() = format!(
                        "便携版 {current} → {latest}\n\n点击「打开发布页」查找便携包。升级前请退出程序，备份 data 和 downloads。MSI 安装版使用独立的数据目录。\n\n{}\n官方发布页：{url}",
                        notes.trim()
                    );
                    self.show("updates");
                    return;
                }
                let signing_ready = self.signing_configured.get();
                let asset_ready = *sha256_verified
                    && *installer_size > 0
                    && installer_name.to_ascii_lowercase().ends_with(".msi");
                let effective_release_url =
                    if (!signing_ready || !asset_ready) && valid_release_url.is_none() {
                        Some(self.ensure_fallback_release_url())
                    } else {
                        valid_release_url
                    };
                *self.update.borrow_mut() = format_update_available_summary(
                    current,
                    latest,
                    notes,
                    installer_name,
                    *installer_size,
                    *sha256_verified,
                    signing_ready,
                    effective_release_url.as_deref(),
                );
                self.set_can_download(signing_ready && asset_ready);
                self.show("updates");
            }
            CoreEvent::UpdateCurrent { current } => {
                *self.update.borrow_mut() = format!("当前已是最新版本：{current}");
                *self.release_url.borrow_mut() = None;
                self.set_busy(false);
                self.set_can_download(false);
                self.set_can_install(false);
                self.set_can_open_release(false);
                self.render();
            }
            CoreEvent::UpdateReady {
                latest,
                installer_path,
                product_name,
                product_version,
                ..
            } => {
                *self.update.borrow_mut() = format!(
                    "更新已下载并校验\n\n版本：{latest}\n产品：{product_name} {product_version}\n安装包：{installer_path}\n\n安装会暂停活动任务并保存断点；保留配置、任务数据库和下载文件。"
                );
                self.set_busy(false);
                self.set_can_download(false);
                self.set_can_install(true);
                self.show("updates");
            }
            CoreEvent::UpdateInstallStarted {
                latest,
                install_log,
                ..
            } => {
                *self.update.borrow_mut() = format!("正在安装 {latest}\n日志：{install_log}");
                self.set_busy(true);
                self.render();
            }
            CoreEvent::UpdateInstallResult {
                status,
                message,
                install_log,
                ..
            } => {
                self.set_busy(false);
                self.set_can_install(false);
                if status != "success" {
                    self.apply_update_failure_guidance(message, Some(install_log));
                } else {
                    *self.update.borrow_mut() = format!("{message}\n日志：{install_log}");
                }
                self.show("updates");
            }
            CoreEvent::DuplicateOffered {
                task_id,
                action,
                message,
                ..
            } => {
                if self.decisions.borrow().len() < 32
                    && !self.decisions.borrow().iter().any(
                        |d| matches!(d, Decision::Duplicate { task_id: id, .. } if id == task_id),
                    )
                {
                    self.decisions.borrow_mut().push_back(Decision::Duplicate {
                        task_id: task_id.clone(),
                        action: action.clone(),
                        message: message.clone(),
                    });
                    self.show_decision();
                }
            }
            CoreEvent::PowerActionPending {
                action,
                title,
                delay_seconds,
            } => {
                // Power countdown is owned exclusively by CompleteWindow in hot_main.rs;
                // record a passive entry in Notification Center without popping a second dialog.
                let label = crate::presenter::power_label(action);
                self.notify(format!("{title} · 将在 {delay_seconds} 秒后执行{label}"));
            }
            CoreEvent::HandoffResolved { task_id, .. } => self.notify(
                if task_id.is_some() {
                    "已接管浏览器下载"
                } else {
                    "已取消本次浏览器下载接管"
                }
                .into(),
            ),
            _ => {}
        }
    }

    fn show_decision(self: &Rc<Self>) {
        let decisions = self.decisions.borrow();
        let Some(next) = decisions.front() else {
            if let Some(decision) = self.decision.borrow().as_ref() {
                let _ = decision.hide();
            }
            return;
        };
        let (title, message, confirm, danger, owner_system) = match next {
            Decision::Duplicate {
                message, action, ..
            } => {
                let (message, label) = match action.as_str() {
                    "open" => (
                        "该链接已下载完成，文件仍在本地。是否打开已有文件？".into(),
                        "打开已有文件",
                    ),
                    "focus" => (
                        "已有相同链接的任务正在处理中，可以在任务列表中查看进度。".into(),
                        "查看已有任务",
                    ),
                    "none" => (
                        "已有相同链接的任务，可以在任务列表中查看详情。".into(),
                        "查看已有任务",
                    ),
                    _ => (message.clone(), "继续已有任务"),
                };
                (
                    "发现重复任务".to_owned(),
                    message,
                    label.to_owned(),
                    false,
                    false,
                )
            }
            Decision::Confirm {
                heading,
                message,
                confirm_label,
                danger,
                owner_system,
                ..
            } => (
                heading.clone(),
                message.clone(),
                confirm_label.clone(),
                *danger,
                *owner_system,
            ),
        };
        drop(decisions);
        let Ok(decision) = self.ensure_decision() else {
            return;
        };
        native_window::inherit_appearance(&decision, &self.main);
        decision.set_heading(title.into());
        decision.set_message(message.into());
        decision.set_confirm_label(confirm.into());
        decision.set_danger(danger);
        if !decision.window().is_visible() {
            decision.invoke_enter();
        }
        let _ = decision.show();
        let owner = if owner_system {
            self.window
                .borrow()
                .as_ref()
                .filter(|w| w.window().is_visible())
                .and_then(|w| native_window::hwnd(w.window()))
                .or_else(|| native_window::hwnd(self.main.window()))
        } else {
            native_window::hwnd(self.main.window())
        };
        native_window::prepare_dialog(&decision, true, true, owner);
    }

    fn decide(self: &Rc<Self>, accepted: bool) {
        if self.decision_request.get().is_some() {
            return;
        }
        if matches!(
            self.decisions.borrow().front(),
            Some(Decision::Confirm { .. })
        ) {
            let entry = self.decisions.borrow_mut().pop_front();
            self.show_decision();
            if accepted {
                if let Some(Decision::Confirm {
                    on_confirm: Some(callback),
                    ..
                }) = entry
                {
                    callback();
                }
            }
            return;
        }
        let command = match self.decisions.borrow().front() {
            Some(Decision::Duplicate {
                task_id, action, ..
            }) if accepted && !matches!(action.as_str(), "focus" | "none") => {
                Some(CoreCommand::TaskAction {
                    task_id: task_id.clone(),
                    action: action.clone(),
                })
            }
            Some(Decision::Duplicate {
                task_id, action, ..
            }) if accepted && matches!(action.as_str(), "focus" | "none") => {
                self.main
                    .invoke_action(format!("focus_task:{task_id}").into());
                None
            }
            _ => None,
        };
        if let Some(command) = command {
            let id = (self.id)();
            if self.send_request(
                id,
                CorePipeRequest::Command {
                    request_id: id,
                    command,
                },
            ) {
                self.decision_request.set(Some(id));
                self.set_decision_busy(true);
            } else if let Some(decision) = self.decision.borrow().as_ref() {
                decision.set_message("命令队列已满，操作尚未提交，请稍后重试。".into());
            }
            return;
        }
        self.decisions.borrow_mut().pop_front();
        self.show_decision();
    }

    pub fn response(self: &Rc<Self>, response: &CorePipeResponse) {
        let id = match response {
            CorePipeResponse::Events { request_id, .. } => Some(*request_id),
            CorePipeResponse::Error { request_id, .. } => *request_id,
            _ => None,
        };
        if self.decision_request.get().is_some() && id == self.decision_request.get() {
            self.decision_request.set(None);
            self.set_decision_busy(false);
            let error = match response {
                CorePipeResponse::Error { message, .. } => Some(message.as_str()),
                CorePipeResponse::Events { events, .. } => events.iter().find_map(|e| {
                    if let CoreEvent::Error { message, .. } = &e.event {
                        Some(message.as_str())
                    } else {
                        None
                    }
                }),
                _ => None,
            };
            if let Some(message) = error {
                if let Some(decision) = self.decision.borrow().as_ref() {
                    decision.set_message(
                        format!("操作未确认成功：{message}\n请检查当前状态后重试。").into(),
                    );
                }
            } else {
                self.decisions.borrow_mut().pop_front();
                self.show_decision();
            }
        }
        match response {
            CorePipeResponse::Error {
                request_id: Some(id),
                message,
                ..
            } if self.pending.borrow_mut().remove(id) => {
                if self.handoff_request.get() == Some(*id) {
                    self.handoff_request.set(None);
                }
                let is_update_req = self.update_request.get() == Some(*id);
                if is_update_req {
                    self.update_request.set(None);
                }
                self.set_busy(false);
                if is_update_req {
                    self.apply_update_failure_guidance(message, None);
                    self.render();
                } else {
                    self.set_notice("error", message.clone());
                }
            }
            CorePipeResponse::Events { request_id, events }
                if self.pending.borrow_mut().remove(request_id) =>
            {
                let is_update_req = self.update_request.get() == Some(*request_id);
                if is_update_req {
                    self.update_request.set(None);
                }
                if let Some(message) = events.iter().find_map(|e| {
                    if let CoreEvent::Error { message, .. } = &e.event {
                        Some(message)
                    } else {
                        None
                    }
                }) {
                    self.set_busy(false);
                    if is_update_req {
                        self.apply_update_failure_guidance(message, None);
                        self.render();
                    } else {
                        self.set_notice("error", message.clone());
                    }
                }
            }
            CorePipeResponse::Handoffs {
                request_id,
                items,
                next,
            } if self.pending.borrow_mut().remove(request_id) => {
                if self.handoff_request.get() != Some(*request_id) {
                    return;
                }
                self.handoff_request.set(None);
                *self.handoffs.borrow_mut() = if items.is_empty() {
                    "没有待恢复的浏览器交接".into()
                } else {
                    items
                        .iter()
                        .filter_map(|text| {
                            let item: serde_json::Value = serde_json::from_str(text).ok()?;
                            Some(format!(
                                "{} · {}",
                                format_handoff_term(item["status"].as_str()),
                                format_handoff_term(item["presentation"].as_str())
                            ))
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                        + if next.is_some() {
                            "\n尚有更多待处理记录"
                        } else {
                            ""
                        }
                };
                self.render();
            }
            _ => {}
        }
    }

    pub fn resynchronize(&self) {
        self.seen.borrow_mut().clear();
        self.set_busy(false);
        self.pending.borrow_mut().clear();
        self.handoff_request.set(None);
        self.decision_request.set(None);
        self.update_request.set(None);
        self.set_decision_busy(false);
    }
}

fn format_handoff_term(raw: Option<&str>) -> &str {
    match raw.map(str::trim).unwrap_or("") {
        "" | "pending" => "等待确认",
        "presented" => "已展示",
        "accepted" | "done" => "已接管",
        "rejected" | "canceled" => "已取消",
        "fallback" => "已回退浏览器",
        other => other,
    }
}

/// Core 提示级别 → 页脚状态语气；未知级别按说明处理。
fn read_bundled_doc(
    file_name: &str,
    install_root: Option<&Path>,
    current_dir: Option<&Path>,
) -> Option<String> {
    if let Some(root) = install_root {
        for ancestor in root.ancestors().take(4) {
            let candidate = ancestor.join(file_name);
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                if !text.trim().is_empty() {
                    return Some(text);
                }
            }
        }
    }
    if let Some(cwd) = current_dir {
        let candidate = cwd.join(file_name);
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn load_legal_and_privacy_text(install_root: Option<&Path>, current_dir: Option<&Path>) -> String {
    let terms = read_bundled_doc("TERMS.md", install_root, current_dir)
        .unwrap_or_else(|| EMBEDDED_TERMS_MD.to_owned());
    let privacy = read_bundled_doc("PRIVACY.md", install_root, current_dir)
        .unwrap_or_else(|| EMBEDDED_PRIVACY_MD.to_owned());
    format!(
        "{}\n\n{}\n\n{}",
        terms.trim(),
        "────────────────────────────────────────────────",
        privacy.trim()
    )
}

fn has_embedded_signing_pin() -> bool {
    is_valid_signing_thumbprint(option_env!("HLS_V7_SIGN_CERT_THUMBPRINT"))
}

fn is_valid_signing_thumbprint(raw: Option<&str>) -> bool {
    let Some(value) = raw else {
        return false;
    };
    let mut digits = 0usize;
    for ch in value.chars().filter(|ch| !ch.is_ascii_whitespace()) {
        if !ch.is_ascii_hexdigit() {
            return false;
        }
        digits += 1;
    }
    digits == 40
}

fn sanitize_github_release_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if !file_dialogs::is_safe_web_url(trimmed) || trimmed.contains('\\') {
        return None;
    }
    let rest = trimmed.get(8..).filter(|_| {
        trimmed
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    })?;
    let (authority, path_and_query) = rest.split_once('/')?;
    if authority.contains('@') || authority.contains(['?', '#']) {
        return None;
    }
    let host_ok = match authority.split_once(':') {
        Some((host, "443")) => host.eq_ignore_ascii_case("github.com"),
        Some(_) => false,
        None => authority.eq_ignore_ascii_case("github.com"),
    };
    if !host_ok || path_and_query.is_empty() {
        return None;
    }
    let path_only = path_and_query.split(['?', '#']).next().unwrap_or("");
    if path_only.is_empty() {
        return None;
    }
    for segment in path_only.split('/') {
        if segment == "." || segment == ".." {
            return None;
        }
        let lower = segment.to_ascii_lowercase();
        if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
            return None;
        }
    }
    Some(format!("https://github.com/{path_and_query}"))
}

#[allow(clippy::too_many_arguments)]
fn format_update_available_summary(
    current: &str,
    latest: &str,
    notes: &str,
    installer_name: &str,
    installer_size: u64,
    sha256_verified: bool,
    signing_ready: bool,
    release_url: Option<&str>,
) -> String {
    let asset_line = if installer_name.trim().is_empty() {
        "安装包资源：未提供 MSI 安装包".to_owned()
    } else {
        format!("{installer_name} · {installer_size} 字节")
    };
    let digest_status = if sha256_verified {
        "已确认"
    } else {
        "缺失，自动下载不可用"
    };
    let mut summary = format!("当前：{current} → 可用：{latest}");
    if !notes.trim().is_empty() {
        summary.push_str(&format!("\n\n{}", notes.trim()));
    }
    summary.push_str(&format!("\n\n{asset_line}\n发布摘要：{digest_status}"));
    if !signing_ready {
        summary.push_str(
            "\n\n当前构建未嵌入代码签名证书指纹，自动更新已停用。请点击「打开发布页」下载最新 MSI 安装包手动升级。",
        );
    } else if !sha256_verified
        || installer_size == 0
        || !installer_name.to_ascii_lowercase().ends_with(".msi")
    {
        summary.push_str("\n\n当前发布未附带可自动校验的 MSI 安装包，请点击下方「打开发布页」前往 GitHub Releases 手动下载更新。");
    }
    if let Some(url) = release_url {
        summary.push_str(&format!("\n官方发布页：{url}"));
    }
    summary
}

fn system_root_dir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn configure_hidden_command(command: &mut std::process::Command) {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
}

#[cfg(windows)]
fn default_browser_prefers_chrome() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let subkey: Vec<u16> =
        "Software\\Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\https\\UserChoice\0"
            .encode_utf16()
            .collect();
    let name: Vec<u16> = "ProgId\0".encode_utf16().collect();
    let mut buffer = [0u16; 128];
    let mut byte_len = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: `HKEY_CURRENT_USER` is a predefined registry handle, `subkey` and `name` are
    // NUL-terminated UTF-16 buffers outliving the synchronous call, `RRF_RT_REG_SZ` restricts the
    // output to a NUL-terminated UTF-16 string, and `buffer`/`byte_len` describe writable stack memory.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut byte_len,
        )
    };
    if status != 0 {
        return false;
    }
    let len = buffer
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
        .to_ascii_lowercase()
        .starts_with("chromehtml")
}

#[cfg(not(windows))]
fn default_browser_prefers_chrome() -> bool {
    false
}

fn ordered_chromium_extension_candidates(
    roots: &[PathBuf],
    prefer_chrome: bool,
) -> Vec<(PathBuf, &'static str)> {
    let chrome_spec = (
        "Google/Chrome/Application/chrome.exe",
        "chrome://extensions",
    );
    let edge_spec = ("Microsoft/Edge/Application/msedge.exe", "edge://extensions");
    let ordered_specs = if prefer_chrome {
        [chrome_spec, edge_spec]
    } else {
        [edge_spec, chrome_spec]
    };
    let mut candidates = Vec::with_capacity(roots.len() * ordered_specs.len());
    for (rel_exe, page) in ordered_specs {
        for root in roots {
            candidates.push((root.join(rel_exe), page));
        }
    }
    candidates
}

fn open_extensions_page() -> Option<&'static str> {
    let prefer_chrome = default_browser_prefers_chrome();
    let roots: Vec<PathBuf> = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    ordered_chromium_extension_candidates(&roots, prefer_chrome)
        .into_iter()
        .find_map(|(path, page)| {
            if !path.is_file() {
                return None;
            }
            std::process::Command::new(path)
                .arg(page)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()
                .map(|_| page)
        })
}

fn open_firefox_debugging_page() -> bool {
    let mut candidates = Vec::new();
    for root in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
    {
        candidates.push(root.join("Firefox Developer Edition/firefox.exe"));
        candidates.push(root.join("Mozilla Firefox/firefox.exe"));
        candidates.push(root.join("Firefox Nightly/firefox.exe"));
    }
    candidates.into_iter().any(|path| {
        path.is_file()
            && std::process::Command::new(path)
                .arg(FIREFOX_DEBUGGING_URL)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok()
    })
}

fn reveal_file_in_explorer(file_path: &Path) -> Result<(), String> {
    if !file_path.is_absolute() || !file_path.is_file() {
        return Err("只能定位已存在的本地文件".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::{
            System::Com::{
                CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            },
            UI::Shell::{
                Common::ITEMIDLIST, ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
            },
        };

        let wide_path: Vec<u16> = file_path.as_os_str().encode_wide().chain(Some(0)).collect();
        if !wide_path[..wide_path.len().saturating_sub(1)].contains(&0) {
            // SAFETY: Initializes or increments the calling thread's STA count using a null reserved
            // pointer and valid `COINIT` flags; `RPC_E_CHANGED_MODE` (`hr < 0`) is handled without uninitializing.
            let com_hr = unsafe {
                CoInitializeEx(
                    std::ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                )
            };
            struct ComApartmentGuard(bool);
            impl Drop for ComApartmentGuard {
                fn drop(&mut self) {
                    if self.0 {
                        // SAFETY: Executed only when `CoInitializeEx` returned `S_OK` or `S_FALSE` (`com_hr >= 0`),
                        // balancing the thread's COM initialization count after Shell calls complete.
                        unsafe {
                            CoUninitialize();
                        }
                    }
                }
            }
            let _com_guard = ComApartmentGuard(com_hr >= 0);

            struct PidlGuard(*mut ITEMIDLIST);
            impl Drop for PidlGuard {
                fn drop(&mut self) {
                    if !self.0.is_null() {
                        // SAFETY: `self.0` was allocated by `ILCreateFromPathW` and is freed exactly once here.
                        unsafe {
                            ILFree(self.0.cast_const());
                        }
                    }
                }
            }

            // SAFETY: `wide_path` is a NUL-terminated UTF-16 path without interior NULs outliving the call.
            let pidl = PidlGuard(unsafe { ILCreateFromPathW(wide_path.as_ptr()) });
            if !pidl.0.is_null() {
                // SAFETY: Per `SHOpenFolderAndSelectItems` contract, passing a valid full item `pidl`
                // with `cidl == 0` and `apidl == null` opens its parent folder in Explorer with that item selected.
                let select_hr = unsafe {
                    SHOpenFolderAndSelectItems(pidl.0.cast_const(), 0, std::ptr::null(), 0)
                };
                if select_hr >= 0 {
                    return Ok(());
                }
            }
        }
    }
    let parent = file_path
        .parent()
        .ok_or_else(|| "无法读取扩展包所在文件夹".to_string())?;
    file_dialogs::open(&parent.to_string_lossy())
}

#[cfg(test)]
mod tests;
